//! Host-owned execution resources shared by the v3 port and the optional legacy adapter.
//! No handlers, service factories or guest policies live here. Input paths,
//! identities, CAS guards and command arguments come from the host event.

use std::path::PathBuf;
use std::sync::Arc;

use agistack_core::fs_port::FsWriteIntent;
use agistack_core::ports::ToolHost;
use agistack_core::SandboxMode;
use agistack_harness::event_contracts::{TOPIC_SANDBOX_CONFIG_UPDATED, TOPIC_TOOLS_CATALOG};
use agistack_plugin_sdk::native::{
    EventEnvelope, PrincipalContext, RuntimeError, RuntimeResult, ScopedHostApi,
};
use agistack_sandbox_docker::DockerHardeningPolicy;
use agistack_tools_builtin::{BuiltinToolCallOptions, BuiltinToolsHost, SandboxBackendMode};
pub use agistack_tools_builtin::{FsLockStripes, DEFAULT_DOCKER_SANDBOX_IMAGE};
use serde_json::{json, Value};

mod bot_ports;
mod delivery;
mod policy;
mod scoped_sandbox_fs;
mod scoped_subprocess;
use agistack_dev_workspace_contracts::WorkspaceAccess;
pub const TOOLS_PLUGIN_ID: &str = "agistack.tools-workspace";
use crate::scoped_subprocess::ScopedHostSubprocessAdapter;
use agistack_harness::event_bridge::resolve_tool_roots;

pub struct ToolResources {
    access: Arc<dyn WorkspaceAccess>,
    startup_root: PathBuf,
    tools: Arc<BuiltinToolsHost>,
    initial_backend: String,
    initial_sandbox_mode: SandboxMode,
    initial_allow_network: bool,
    initial_timeout_ms: u64,
    initial_docker_image: String,
    enforce_docker: bool,
    docker_hardening: DockerHardeningPolicy,
}

impl ToolResources {
    pub fn from_config(
        access: Arc<dyn WorkspaceAccess>,
        workspace_root: PathBuf,
        initial_backend: String,
        initial_sandbox_mode: SandboxMode,
        initial_allow_network: bool,
        initial_timeout_ms: u64,
        initial_docker_image: String,
    ) -> Self {
        let workspace_root = workspace_root.canonicalize().unwrap_or(workspace_root);
        let tools = Arc::new(BuiltinToolsHost::new(&workspace_root, "default"));
        tools.set_allow_network(initial_allow_network);
        tools.set_sandbox_backend(
            SandboxBackendMode::parse(&initial_backend).unwrap_or(SandboxBackendMode::Local),
        );
        tools.set_sandbox_mode(initial_sandbox_mode);
        tools.set_docker_image(&initial_docker_image);
        Self {
            access,
            startup_root: workspace_root,
            tools,
            initial_backend,
            initial_sandbox_mode,
            initial_allow_network,
            initial_timeout_ms,
            initial_docker_image,
            enforce_docker: false,
            docker_hardening: DockerHardeningPolicy::default(),
        }
    }

    pub fn with_enforce_docker(mut self, enforce_docker: bool) -> Self {
        self.enforce_docker = enforce_docker;
        if enforce_docker {
            let resolved = match SandboxBackendMode::parse(&self.initial_backend) {
                Some(SandboxBackendMode::CubeSandbox) => SandboxBackendMode::CubeSandbox,
                _ => SandboxBackendMode::Docker,
            };
            self.initial_backend = resolved.as_str().to_string();
            self.tools.set_sandbox_backend(resolved);
        }
        self
    }

    pub fn with_docker_hardening(mut self, docker_hardening: DockerHardeningPolicy) -> Self {
        self.docker_hardening = docker_hardening;
        self
    }

    pub fn with_file_locks(mut self, locks: agistack_tools_builtin::FsLockStripes) -> Self {
        self.tools = Arc::new((*self.tools).clone().with_file_locks(locks));
        self
    }

    #[cfg(feature = "test-support")]
    pub fn test_tools(&self) -> Arc<BuiltinToolsHost> {
        self.tools.clone()
    }

    pub fn workspace_roots(&self) -> Vec<PathBuf> {
        self.tools.workspace_roots()
    }

    pub fn sandbox_settings(&self) -> (SandboxBackendMode, SandboxMode, bool, String) {
        (
            self.tools.sandbox_backend(),
            self.tools.sandbox_mode(),
            self.tools.allow_network(),
            self.tools.docker_image(),
        )
    }
}

fn resolve_enforced_cloud_backend(
    raw: Option<&str>,
    fallback: SandboxBackendMode,
) -> SandboxBackendMode {
    match raw.and_then(SandboxBackendMode::parse) {
        Some(SandboxBackendMode::CubeSandbox) => SandboxBackendMode::CubeSandbox,
        Some(SandboxBackendMode::Docker) => SandboxBackendMode::Docker,
        _ => match fallback {
            SandboxBackendMode::CubeSandbox => SandboxBackendMode::CubeSandbox,
            _ => SandboxBackendMode::Docker,
        },
    }
}

fn apply_workspace_tools_settings(
    tools: &BuiltinToolsHost,
    val: &Value,
    enforce_docker: bool,
    enforced_default: SandboxBackendMode,
) {
    if let Some(allow) = val.get("allow_network").and_then(Value::as_bool) {
        tools.set_allow_network(allow);
    }
    if enforce_docker {
        let next = resolve_enforced_cloud_backend(
            val.get("backend").and_then(Value::as_str),
            enforced_default,
        );
        tools.set_sandbox_backend(next);
    } else if let Some(backend) = val.get("backend").and_then(Value::as_str) {
        if let Some(mode) = SandboxBackendMode::parse(backend) {
            tools.set_sandbox_backend(mode);
        }
    }
    if let Some(s_mode) = val.get("sandbox_mode").and_then(Value::as_str) {
        if let Some(parsed) = SandboxMode::parse(s_mode) {
            tools.set_sandbox_mode(parsed);
        }
    }
    if let Some(img) = val.get("docker_image").and_then(Value::as_str) {
        if !img.trim().is_empty() {
            tools.set_docker_image(img);
        }
    }
}

fn normalize_enforced_docker_settings(
    raw: &Value,
    enforced_default: SandboxBackendMode,
    default_docker_image: &str,
    default_sandbox_mode: SandboxMode,
    default_allow_network: bool,
    default_timeout_ms: u64,
) -> Value {
    let mut obj = raw.as_object().cloned().unwrap_or_default();
    let valid_backend = resolve_enforced_cloud_backend(
        obj.get("backend").and_then(Value::as_str),
        enforced_default,
    );
    obj.insert("backend".to_string(), json!(valid_backend.as_str()));
    let valid_image = obj
        .get("docker_image")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| default_docker_image.to_string());
    obj.insert("docker_image".to_string(), json!(valid_image));
    let valid_mode = obj
        .get("sandbox_mode")
        .and_then(Value::as_str)
        .and_then(SandboxMode::parse)
        .unwrap_or(default_sandbox_mode);
    obj.insert("sandbox_mode".to_string(), json!(valid_mode.as_str()));
    let valid_allow = obj
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(default_allow_network);
    obj.insert("allow_network".to_string(), json!(valid_allow));
    let valid_timeout = obj
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .filter(|ms| (1_000..=300_000).contains(ms))
        .unwrap_or(default_timeout_ms);
    obj.insert("timeout_ms".to_string(), json!(valid_timeout));
    Value::Object(obj)
}

pub struct Session {
    host: ScopedHostApi,
    root: PathBuf,
    tools: Arc<BuiltinToolsHost>,
    session_tools: Arc<BuiltinToolsHost>,
    enforced_backend: Option<SandboxBackendMode>,
    docker_hardening: DockerHardeningPolicy,
}

impl ToolResources {
    pub async fn mount(&self, host: &ScopedHostApi) -> RuntimeResult<Session> {
        // A private candidate must leave no settings writes or broadcasts on rollback.
        let defer = host.has_stream_policy() || host.manifest().schema_version == "3.0";
        let enforced_default =
            resolve_enforced_cloud_backend(Some(&self.initial_backend), SandboxBackendMode::Docker);
        let mut initial_settings = host.settings_get();
        if self.enforce_docker {
            let normalized = normalize_enforced_docker_settings(
                &initial_settings,
                enforced_default,
                &self.initial_docker_image,
                self.initial_sandbox_mode,
                self.initial_allow_network,
                self.initial_timeout_ms,
            );
            if normalized != initial_settings {
                initial_settings = normalized;
                if defer {
                    let normalized = initial_settings.clone();
                    let api = host.clone();
                    host.on_published(move || async move {
                        let _ = api.settings_update(normalized);
                    })?;
                } else {
                    let _ = host.settings_update(initial_settings.clone());
                }
            }
        }
        apply_workspace_tools_settings(
            &self.tools,
            &initial_settings,
            self.enforce_docker,
            enforced_default,
        );
        let initial_timeout_ms = initial_settings
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .filter(|&ms| ms != self.initial_timeout_ms);

        // Bot terminals retain their own backend selection and approval bindings.
        // Desktop sessions share the live access policy but always use the local OS.
        let enforced_backend = if self.enforce_docker {
            Some(enforced_default)
        } else if host.runtime_profile().eq_ignore_ascii_case("desktop") {
            Some(SandboxBackendMode::Local)
        } else {
            None
        };
        let session_tools = match enforced_backend {
            Some(backend) if !self.enforce_docker => {
                Arc::new(self.tools.clone_with_sandbox_backend(backend))
            }
            _ => Arc::clone(&self.tools),
        };
        {
            let bt = Arc::clone(&self.tools);
            let h = host.clone();
            let enforce_docker = self.enforce_docker;
            host.on_settings_change(move |val| {
                if !h.is_current() {
                    return;
                }
                apply_workspace_tools_settings(&bt, val, enforce_docker, enforced_default);
                let timeout = val.get("timeout_ms").and_then(Value::as_u64);
                let h_bg = h.clone();
                let payload = json!({ "timeout_ms": timeout });
                tokio::spawn(async move {
                    if !h_bg.is_current() {
                        return;
                    }
                    let _ = h_bg
                        .events_publish(
                            &PrincipalContext::system(),
                            TOPIC_SANDBOX_CONFIG_UPDATED,
                            payload,
                        )
                        .await;
                });
            });
        }

        let bt = Arc::clone(&self.tools);
        self.access
            .subscribe_with_optional_reload(
                host,
                Arc::new(move |roots, _| bt.set_workspace_roots(roots)),
            )
            .await?;

        if let Some(timeout) = initial_timeout_ms {
            let api = host.clone();
            let announce = move || async move {
                let _ = api
                    .events_publish(
                        &PrincipalContext::system(),
                        TOPIC_SANDBOX_CONFIG_UPDATED,
                        json!({ "timeout_ms": timeout }),
                    )
                    .await;
            };
            if defer {
                host.on_published(announce)?;
            } else {
                announce().await;
            }
        }

        Ok(Session {
            host: host.clone(),
            root: self.startup_root.clone(),
            tools: self.tools.clone(),
            session_tools,
            enforced_backend,
            docker_hardening: self.docker_hardening.clone(),
        })
    }
}

impl Session {
    pub fn names(&self) -> Vec<String> {
        self.tools.list_tools()
    }

    pub fn catalog(&self, supplied: Value) -> RuntimeResult<Value> {
        let defs = policy::catalog(&self.tools, supplied)?;
        let catalog_items: Vec<Value> = defs
            .iter()
            .map(|d| {
                let risk = self.tools.tool_risk(&d.name);
                json!({
                    "plugin_id": TOOLS_PLUGIN_ID,
                    "name": d.name,
                    "description": d.description,
                    "input_schema": d.input_schema,
                    "read_only": risk.read_only,
                    "mutating": risk.mutating,
                    "elevated": risk.elevated,
                })
            })
            .collect();

        Ok(Value::Array(catalog_items))
    }

    pub async fn status(&self, actor: &PrincipalContext) -> Value {
        let tools_c = &self.session_tools;
        let avail = self
            .host
            .sandbox_availability(actor)
            .await
            .unwrap_or_default();
        json!({
                            "tools": tools_c.list_tools(),
                            "sandbox_backend": tools_c.sandbox_backend().as_str(),
                            "sandbox_mode": tools_c.sandbox_mode().as_str(),
                            "docker_image": tools_c.docker_image(),
                            "enforced_backend": self.enforced_backend.map(SandboxBackendMode::as_str),
                            "docker_hardening": self.docker_hardening,
                            "os_confinement_available": avail.os_confinement_available,
                            "docker_available": avail.docker_available,

        })
    }

    /// Interpret only the operation attached to the original event. The guest
    /// can choose bounded defaults and describe a catalog, never supply a target.
    pub async fn event(&self, env: EventEnvelope, request: Value) -> RuntimeResult<Value> {
        let host_inner = self.host.clone();
        if env.topic == TOPIC_TOOLS_CATALOG {
            host_inner.require_capability(&env.tenant_id, "event:intercept:tools.catalog")?;
            return self.catalog(request["catalog"].clone());
        }
        host_inner.require_capability(&env.tenant_id, &format!("event:handle:{}", env.topic))?;
        match env.topic.as_str() {
            bot_ports::REFERENCE => return bot_ports::reference(host_inner, env).await,
            bot_ports::ROOT | bot_ports::WORKSPACE => {
                let definitions = policy::catalog(&self.tools, request["catalog"].clone())?;
                return bot_ports::workspace(
                    host_inner,
                    env,
                    self.root.clone(),
                    self.tools.clone(),
                    definitions.into(),
                    request["plan"].clone(),
                )
                .await;
            }
            _ => {}
        }
        let name = env
            .topic
            .strip_prefix("tools.invoke.")
            .filter(|name| self.names().iter().any(|n| n == name))
            .ok_or_else(|| RuntimeError::Other("unknown workspace resource".into()))?
            .to_owned();
        let is_cloud = host_inner.runtime_profile().eq_ignore_ascii_case("cloud");
        let tools_c = self.session_tools.clone();
        let mut args = env
            .payload
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| env.payload.clone());
        let session_id = env
            .payload
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string);

        let selected = policy::validate_plan(&name, &mut args, request["plan"].clone())?;
        // The same verified plan and authenticated event protect both local
        // and remote captures. Only the host receives the selected file bytes.
        if name == "read" {
            if let (Some(sid), Some(id), Some(path)) = (
                session_id.as_deref(),
                env.payload["call_id"].as_str(),
                args["path"].as_str(),
            ) {
                if agistack_harness::attachments::capture_expected(sid, id, path) {
                    return delivery::capture(&host_inner, &tools_c, &env, path).await;
                }
            }
        }
        if host_inner.sandbox_uses_remote_fs(session_id.as_deref())
            && scoped_sandbox_fs::is_remote_fs_tool(&name)
        {
            let principal = env.to_principal();
            let output = scoped_sandbox_fs::invoke_remote_fs_tool(
                &host_inner,
                &principal,
                session_id.as_deref(),
                &name,
                &args,
            )
            .await?;
            return Ok(json!({ "output": selected.present_remote(output) }));
        }

        let snapshot = tools_c.workspace_roots();
        let (env, roots) = resolve_tool_roots(env, snapshot, is_cloud).await?;

        let fs_intent: Option<FsWriteIntent> = match env.payload.get("fs_guard") {
            Some(v) if !v.is_null() => Some(
                serde_json::from_value(v.clone())
                    .map_err(|e| RuntimeError::Other(format!("invalid fs_guard payload: {e}")))?,
            ),
            _ => None,
        };

        host_inner.require_capability(&env.tenant_id, &format!("event:handle:{}", env.topic))?;
        let raw = serde_json::to_string(&args).map_err(|e| RuntimeError::Other(e.to_string()))?;
        if name == "web_fetch" && roots.is_empty() {
            let output = agistack_tools_builtin::exec_tools::tool_web_fetch(&raw)
                .await
                .map_err(|e| map_tool_error(&env, e))?;
            return Ok(json!({"output": selected.present(output)?}));
        }
        let guarded = matches!(
            fs_intent,
            Some(FsWriteIntent::ReplaceIfVersion { .. } | FsWriteIntent::CreateIfAbsent)
        );
        let tools_c = policy::guarded(&host_inner, &tools_c, &env.tenant_id, &env.topic, guarded);
        let scoped_subproc = ScopedHostSubprocessAdapter::new(
            host_inner,
            env.to_principal(),
            tools_c.sandbox_backend().as_str(),
            tools_c.docker_image(),
        )
        .with_session_id(session_id);

        let output = tools_c
            .call_with_roots(
                &name,
                &raw,
                &roots,
                BuiltinToolCallOptions {
                    workspace_root: None,
                    fs_intent,
                    subprocess: Some(&scoped_subproc),
                },
            )
            .await
            .map_err(|e| map_tool_error(&env, e))?;
        Ok(json!({ "output": selected.present(output)? }))
    }
}

fn map_tool_error(
    env: &agistack_plugin_sdk::native::EventEnvelope,
    err: agistack_core::ports::CoreError,
) -> RuntimeError {
    match err {
        agistack_core::ports::CoreError::ToolRejected(msg) => env.reject_tool(msg),
        other => RuntimeError::Other(other.to_string()),
    }
}

#[cfg(test)]
mod web_fetch_rejection_tests {
    use super::*;
    use agistack_core::ports::CoreError;
    use agistack_harness::event_contracts::tool_invoke_topic;
    use agistack_plugin_sdk::native::EventEnvelope;

    #[test]
    fn map_tool_error_preserves_non_rejected_ssrf_and_forwards_rejection_reason() {
        let env = EventEnvelope::new(
            tool_invoke_topic("web_fetch"),
            "agistack.agent-runtime",
            &PrincipalContext::local_desktop(),
            json!({"session_id": "s1", "arguments": {}}),
        );
        let rejected = map_tool_error(
            &env,
            CoreError::ToolRejected("invalid web_fetch args".into()),
        );
        assert!(rejected.to_string().contains("invalid web_fetch args"));
        let ssrf = map_tool_error(
            &env,
            CoreError::Tool("SSRF_DENIED: disallowed URL scheme 'file'".into()),
        );
        assert!(matches!(ssrf, RuntimeError::Other(ref msg) if msg.contains("SSRF_DENIED")));
    }
}
