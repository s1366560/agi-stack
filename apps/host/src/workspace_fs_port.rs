//! Fail-closed Host EventBus port (`host.workspace_fs`, `host_port:workspace_fs`)
//! giving zero-privilege standalone Wasm/Process guests logical, policy-checked
//! read/write/fingerprint access to authorized workspace roots without ambient FS.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agistack_agent_runtime_contracts::{AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_CMD_AUTHORIZE};
use agistack_dev_workspace_contracts::{DEV_WORKSPACE_PLUGIN_ID, TOPIC_WORKSPACE_SNAPSHOT};
use agistack_runtime::{
    EventEnvelope, HostKernel, PermissionGrantTable, PrincipalContext, RuntimeError, RuntimeResult,
    ScopedIdentityPort, CAP_HOST_PORT_WORKSPACE_FS, HOST_WORKSPACE_FS,
};
use agistack_workspace_policy::dev_workspace_fs::{
    validate_mounted_root, validate_workspace_root_allowed,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::workspace_fs_ops::{
    compute_dirs_fingerprint, list_dir_entries, list_tree_entries, parse_safe_rel_segments,
    read_text_file, workspace_token, write_atomic_file, SymlinkPolicy, MAX_READ_BYTES,
    MAX_TREE_DEPTH, MAX_TREE_ENTRIES,
};

const CAP_WORKSPACE_FS: &str = "event:request:host.workspace_fs";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FsScope {
    ActiveWorkspace,
    SessionCall,
    Session,
    UserHome,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum WorkspaceFsRequest {
    Roots {
        scope: FsScope,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        create_if_missing: bool,
    },
    ListDir {
        scope: FsScope,
        #[serde(default)]
        root_index: usize,
        #[serde(default)]
        rel_path: String,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        symlink_policy: SymlinkPolicy,
    },
    ListTree {
        scope: FsScope,
        #[serde(default)]
        root_index: usize,
        #[serde(default)]
        rel_path: String,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default = "default_tree_depth")]
        max_depth: usize,
        #[serde(default = "default_tree_entries")]
        max_entries: usize,
        #[serde(default)]
        symlink_policy: SymlinkPolicy,
    },
    ReadText {
        scope: FsScope,
        #[serde(default)]
        root_index: usize,
        rel_path: String,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default = "default_max_bytes")]
        max_bytes: usize,
        #[serde(default)]
        truncate: bool,
        #[serde(default)]
        include_file_version: bool,
        #[serde(default)]
        symlink_policy: SymlinkPolicy,
    },
    WriteAtomic {
        scope: FsScope,
        #[serde(default)]
        root_index: usize,
        rel_path: String,
        content: String,
        #[serde(default)]
        expected_file_version: Option<String>,
        #[serde(default)]
        expected_workspace_token: Option<String>,
        #[serde(default)]
        create_dirs: bool,
        #[serde(default)]
        required_permission: Option<String>,
    },
    FingerprintDiff {
        watcher_id: String,
        scopes: Vec<FsScope>,
        dirs: Vec<String>,
        #[serde(default)]
        skip_names: Vec<String>,
    },
}

fn default_tree_depth() -> usize {
    MAX_TREE_DEPTH
}

fn default_tree_entries() -> usize {
    MAX_TREE_ENTRIES
}

fn default_max_bytes() -> usize {
    MAX_READ_BYTES
}

#[derive(Default)]
struct WatcherState {
    hashes: BTreeMap<(String, u64, String), String>,
    registered_activations: BTreeSet<(String, u64)>,
}

struct WorkspaceFsAuthority {
    kernel: HostKernel,
    default_workspace_root: PathBuf,
    permissions: PermissionGrantTable,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
    dev_workspace_seen: AtomicBool,
    watchers: Arc<Mutex<WatcherState>>,
}

pub(crate) fn register(
    kernel: &HostKernel,
    default_workspace_root: PathBuf,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
) -> RuntimeResult<()> {
    let authority = Arc::new(WorkspaceFsAuthority {
        kernel: kernel.clone(),
        default_workspace_root: default_workspace_root
            .canonicalize()
            .unwrap_or(default_workspace_root),
        permissions: kernel.permissions().clone(),
        identity,
        dev_workspace_seen: AtomicBool::new(false),
        watchers: Arc::new(Mutex::new(WatcherState::default())),
    });
    let bus = kernel.events();
    let effects = kernel.context().effects();
    bus.register_metadata_only("host", &[HOST_WORKSPACE_FS.to_owned()], effects);
    bus.handle(
        "host",
        HOST_WORKSPACE_FS,
        Arc::new(move |env| {
            let auth = Arc::clone(&authority);
            Box::pin(async move { auth.execute(env).await })
        }),
        effects,
    )?;
    kernel.register_host_capability(CAP_HOST_PORT_WORKSPACE_FS);
    Ok(())
}

fn event_principal(env: &EventEnvelope) -> PrincipalContext {
    let mut principal = env.to_principal();
    if !env.caller_superadmin && env.caller_auth_method == "session_tool" {
        principal.auth_method = "session_tool".into();
    }
    principal
}

fn user_home_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    home.canonicalize().ok().filter(|p| p.is_dir())
}

fn check_user_home_rel(rel_path: &str) -> Result<(), (u16, String)> {
    let segs = parse_safe_rel_segments(rel_path)?;
    let Some(first) = segs.first().map(String::as_str) else {
        return Err((
            403,
            "user_home access requires a .agistack, .agents, or .dsh subdirectory".into(),
        ));
    };
    if matches!(first, ".agistack" | ".agents" | ".dsh") {
        Ok(())
    } else {
        Err((
            403,
            "user_home access is restricted to .agistack, .agents, and .dsh".into(),
        ))
    }
}

impl WorkspaceFsAuthority {
    fn is_cloud(&self) -> bool {
        self.kernel.context().label() == "cloud"
    }

    fn is_dynamic(&self) -> bool {
        matches!(self.kernel.context().label(), "desktop" | "test")
    }

    fn authorize_caller(&self, env: &EventEnvelope, p: &PrincipalContext) -> RuntimeResult<()> {
        let plugin = env.source_plugin.trim();
        if plugin.is_empty()
            || p.tenant_id.trim().is_empty()
            || p.tenant_id == "*"
            || p.user_id.is_empty()
            || matches!(p.auth_method.as_str(), "none" | "anonymous")
        {
            return Err(RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: CAP_WORKSPACE_FS.into(),
                reason: "invalid host.workspace_fs caller identity".into(),
            });
        }
        self.permissions
            .check_plugin_capability(plugin, &p.tenant_id, CAP_WORKSPACE_FS)
            .map_err(|reason| RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: CAP_WORKSPACE_FS.into(),
                reason,
            })?;
        if p.auth_method != "session_tool"
            && !matches!(p.auth_method.as_str(), "system" | "local_ipc" | "local_dev")
        {
            if let Some(identity) = &self.identity {
                let live = identity
                    .principal_for(&p.tenant_id, &p.user_id)
                    .ok_or_else(|| RuntimeError::PermissionDenied {
                        plugin: plugin.to_owned(),
                        capability: CAP_WORKSPACE_FS.into(),
                        reason: "caller is no longer an active tenant member".into(),
                    })?;
                if live.tenant_id != p.tenant_id || live.user_id != p.user_id {
                    return Err(RuntimeError::PermissionDenied {
                        plugin: plugin.to_owned(),
                        capability: CAP_WORKSPACE_FS.into(),
                        reason: "caller identity mismatch".into(),
                    });
                }
            }
        }
        Ok(())
    }

    async fn resolve_active_workspace_roots(&self) -> (Vec<PathBuf>, u32) {
        if self.is_dynamic() {
            let snap_env = EventEnvelope::new(
                TOPIC_WORKSPACE_SNAPSHOT,
                "host",
                &PrincipalContext::system(),
                json!({}),
            );
            if let Ok(payload) = self
                .kernel
                .events()
                .request_to_in(self.kernel.scope(), DEV_WORKSPACE_PLUGIN_ID, snap_env)
                .await
            {
                let rev = payload
                    .get("revision")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let raw_roots: Vec<String> = payload
                    .get("roots")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .or_else(|| {
                        payload
                            .get("root")
                            .and_then(Value::as_str)
                            .map(|s| vec![s.to_owned()])
                    })
                    .unwrap_or_default();
                let validated: Vec<PathBuf> = raw_roots
                    .into_iter()
                    .filter_map(|raw| {
                        let p = PathBuf::from(raw).canonicalize().ok()?;
                        validate_mounted_root(&p).ok()?;
                        Some(p)
                    })
                    .collect();
                if !validated.is_empty() {
                    self.dev_workspace_seen.store(true, Ordering::Release);
                    return (validated, rev);
                }
                if self.dev_workspace_seen.load(Ordering::Acquire) {
                    return (Vec::new(), rev);
                }
            } else if self.dev_workspace_seen.load(Ordering::Acquire) {
                // dev-workspace was previously active and is now deactivated/unavailable.
                return (Vec::new(), 0);
            }
        }
        let fallback = self
            .default_workspace_root
            .canonicalize()
            .ok()
            .filter(|p| p.is_dir() && validate_workspace_root_allowed(p).is_ok());
        match fallback {
            Some(root) => (vec![root], 0),
            None => (Vec::new(), 0),
        }
    }

    async fn resolve_session_call_roots(&self, principal: &PrincipalContext) -> RuntimeResult<Vec<PathBuf>> {
        let Some(turn_ctx) = agistack_harness::event_bridge::current_turn_workspace() else {
            return Err(RuntimeError::PermissionDenied {
                plugin: "host.workspace_fs".into(),
                capability: CAP_WORKSPACE_FS.into(),
                reason: "session_call scope requires an active Host-attested turn context".into(),
            });
        };
        let (available, _) = self.resolve_active_workspace_roots().await;
        let is_cloud = self.is_cloud();
        let mut payload = json!({ "session_id": turn_ctx.session_id });
        if let Some(root) = &turn_ctx.workspace_root {
            payload["workspace_root"] = json!(root);
        }
        if let Some(snap) = &turn_ctx.workspace_snapshot {
            payload["workspace_snapshot"] = json!(snap);
        }
        let tool_principal = PrincipalContext {
            tenant_id: principal.tenant_id.clone(),
            user_id: format!("session:{}", turn_ctx.session_id),
            email: String::new(),
            role: "member".into(),
            permissions: BTreeSet::new(),
            auth_method: "session_tool".into(),
        };
        let attested_env = EventEnvelope::new(
            &turn_ctx.origin_topic,
            AGENT_RUNTIME_PLUGIN_ID,
            &tool_principal,
            payload,
        );
        let binding_pair = turn_ctx.binding.clone();
        let sid = turn_ctx.session_id.clone();
        tokio::task::spawn_blocking(move || {
            agistack_workspace_policy::resolve_scoped_call_roots(
                &attested_env,
                available,
                is_cloud,
                binding_pair
                    .as_ref()
                    .map(|b| (sid.as_str(), b.as_ref())),
            )
        })
        .await
        .map_err(|e| RuntimeError::Other(e.to_string()))?
    }

    async fn resolve_session_roots(
        &self,
        principal: &PrincipalContext,
        session_id: &str,
        create_if_missing: bool,
    ) -> RuntimeResult<Vec<PathBuf>> {
        let auth_env = EventEnvelope::new(
            TOPIC_AGENT_CMD_AUTHORIZE,
            "host",
            principal,
            json!({
                "session_id": session_id,
                "create_if_missing": create_if_missing,
                "include_workspace": true,
            }),
        );
        let scope_reply = self
            .kernel
            .events()
            .request_to_in(self.kernel.scope(), AGENT_RUNTIME_PLUGIN_ID, auth_env)
            .await?;
        let (active_roots, _) = self.resolve_active_workspace_roots().await;
        if let Some(val) = scope_reply
            .get("workspace_binding")
            .filter(|v| !v.is_null())
        {
            if !self.is_dynamic()
                || scope_reply["tenant_id"] != "default"
                || scope_reply["session_id"] != session_id
            {
                return Err(RuntimeError::PermissionDenied {
                    plugin: "host.workspace_fs".into(),
                    capability: CAP_WORKSPACE_FS.into(),
                    reason: "invalid session workspace binding".into(),
                });
            }
            let binding: agistack_core::agent::session::SessionWorkspaceBinding =
                serde_json::from_value(val.clone())
                    .map_err(|_| RuntimeError::Other("invalid session workspace binding".into()))?;
            if binding.is_no_workspace() {
                return Ok(Vec::new());
            }
            let paths = tokio::task::spawn_blocking(move || {
                agistack_workspace_policy::bound_workspace_roots(&binding)
            })
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))?
            .map_err(RuntimeError::Other)?;
            if paths.first().and_then(|p| p.to_str()) != scope_reply["workspace_root"].as_str() {
                return Err(RuntimeError::PermissionDenied {
                    plugin: "host.workspace_fs".into(),
                    capability: CAP_WORKSPACE_FS.into(),
                    reason: "session primary workspace folder mismatch".into(),
                });
            }
            return Ok(paths);
        }
        Ok(active_roots)
    }

    async fn resolve_roots_for_scope(
        &self,
        scope: FsScope,
        principal: &PrincipalContext,
        session_id: Option<&str>,
        create_if_missing: bool,
    ) -> RuntimeResult<(Vec<PathBuf>, u32)> {
        match scope {
            FsScope::ActiveWorkspace => Ok(self.resolve_active_workspace_roots().await),
            FsScope::SessionCall => Ok((self.resolve_session_call_roots(principal).await?, 0)),
            FsScope::Session => {
                let sid = session_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| RuntimeError::Other("session_id is required".into()))?;
                Ok((
                    self.resolve_session_roots(principal, sid, create_if_missing)
                        .await?,
                    0,
                ))
            }
            FsScope::UserHome => {
                if self.is_cloud() {
                    return Ok((Vec::new(), 0));
                }
                match user_home_dir() {
                    Some(home) => Ok((vec![home], 0)),
                    None => Ok((Vec::new(), 0)),
                }
            }
        }
    }

    fn ensure_watcher_cleanup(&self, plugin: &str, activation: u64) {
        if activation == 0 {
            return;
        }
        let should_register = {
            let Ok(mut guard) = self.watchers.lock() else {
                return;
            };
            guard
                .registered_activations
                .insert((plugin.to_owned(), activation))
        };
        if !should_register {
            return;
        }
        let watchers = Arc::clone(&self.watchers);
        let plugin_owned = plugin.to_owned();
        let _ = self
            .kernel
            .on_activation_dispose(plugin, activation, move || {
                if let Ok(mut guard) = watchers.lock() {
                    guard
                        .registered_activations
                        .remove(&(plugin_owned.clone(), activation));
                    guard
                        .hashes
                        .retain(|(p, act, _), _| !(p == &plugin_owned && *act == activation));
                }
            });
    }

    async fn execute(&self, env: EventEnvelope) -> RuntimeResult<Value> {
        let principal = event_principal(&env);
        self.authorize_caller(&env, &principal)?;
        let plugin = env.source_plugin.clone();
        let req: WorkspaceFsRequest = serde_json::from_value(env.payload)
            .map_err(|e| RuntimeError::Other(format!("invalid host.workspace_fs request: {e}")))?;

        match req {
            WorkspaceFsRequest::Roots {
                scope,
                session_id,
                create_if_missing,
            } => {
                let (roots, revision) = self
                    .resolve_roots_for_scope(
                        scope,
                        &principal,
                        session_id.as_deref(),
                        create_if_missing,
                    )
                    .await?;
                let items: Vec<Value> = roots
                    .iter()
                    .enumerate()
                    .map(|(idx, root)| {
                        let name = root
                            .file_name()
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("workspace");
                        json!({
                            "root_index": idx,
                            "name": name,
                            "display_path": root.to_string_lossy(),
                            "workspace_token": workspace_token(root),
                        })
                    })
                    .collect();
                Ok(json!({
                    "roots": items,
                    "revision": revision,
                    "dynamic": self.is_dynamic(),
                    "is_cloud": self.is_cloud(),
                }))
            }
            WorkspaceFsRequest::ListDir {
                scope,
                root_index,
                rel_path,
                session_id,
                symlink_policy,
            } => {
                if scope == FsScope::UserHome {
                    if self.is_cloud() {
                        return Ok(json!({ "exists": false, "entries": [] }));
                    }
                    check_user_home_rel(&rel_path).map_err(|(_, m)| RuntimeError::Other(m))?;
                }
                let (roots, _) = self
                    .resolve_roots_for_scope(scope, &principal, session_id.as_deref(), false)
                    .await?;
                let Some(root) = roots.get(root_index).cloned() else {
                    return Ok(json!({ "exists": false, "entries": [] }));
                };
                tokio::task::spawn_blocking(move || {
                    list_dir_entries(&root, &rel_path, symlink_policy)
                })
                .await
                .map_err(|e| RuntimeError::Other(e.to_string()))?
                .map_err(|(code, msg)| map_fs_err(&plugin, code, msg))
            }
            WorkspaceFsRequest::ListTree {
                scope,
                root_index,
                rel_path,
                session_id,
                max_depth,
                max_entries,
                symlink_policy,
            } => {
                if scope == FsScope::UserHome {
                    if self.is_cloud() {
                        return Ok(json!({ "exists": false, "truncated": false, "entries": [] }));
                    }
                    check_user_home_rel(&rel_path).map_err(|(_, m)| RuntimeError::Other(m))?;
                }
                let (roots, _) = self
                    .resolve_roots_for_scope(scope, &principal, session_id.as_deref(), false)
                    .await?;
                let Some(root) = roots.get(root_index).cloned() else {
                    return Ok(json!({ "exists": false, "truncated": false, "entries": [] }));
                };
                tokio::task::spawn_blocking(move || {
                    list_tree_entries(&root, &rel_path, max_depth, max_entries, symlink_policy)
                })
                .await
                .map_err(|e| RuntimeError::Other(e.to_string()))?
                .map_err(|(code, msg)| map_fs_err(&plugin, code, msg))
            }
            WorkspaceFsRequest::ReadText {
                scope,
                root_index,
                rel_path,
                session_id,
                max_bytes,
                truncate,
                include_file_version,
                symlink_policy,
            } => {
                if scope == FsScope::UserHome {
                    if self.is_cloud() {
                        return Ok(json!({ "exists": false }));
                    }
                    check_user_home_rel(&rel_path).map_err(|(_, m)| RuntimeError::Other(m))?;
                }
                let (roots, _) = self
                    .resolve_roots_for_scope(scope, &principal, session_id.as_deref(), false)
                    .await?;
                let Some(root) = roots.get(root_index).cloned() else {
                    return Ok(json!({ "exists": false }));
                };
                tokio::task::spawn_blocking(move || {
                    read_text_file(
                        &root,
                        &rel_path,
                        max_bytes,
                        truncate,
                        include_file_version,
                        symlink_policy,
                    )
                })
                .await
                .map_err(|e| RuntimeError::Other(e.to_string()))?
                .map_err(|(code, msg)| map_fs_err(&plugin, code, msg))
            }
            WorkspaceFsRequest::WriteAtomic {
                scope,
                root_index,
                rel_path,
                content,
                expected_file_version,
                expected_workspace_token,
                create_dirs,
                required_permission,
            } => {
                if scope != FsScope::ActiveWorkspace || root_index != 0 {
                    return Err(RuntimeError::PermissionDenied {
                        plugin,
                        capability: CAP_WORKSPACE_FS.into(),
                        reason: "write_atomic is only allowed on primary active_workspace root"
                            .into(),
                    });
                }
                if self.is_cloud() && !principal.is_platform_superadmin() {
                    return Err(RuntimeError::PermissionDenied {
                        plugin,
                        capability: CAP_WORKSPACE_FS.into(),
                        reason: "cloud workspace writes require platform superadmin".into(),
                    });
                }
                if let Some(perm) = required_permission.as_deref() {
                    let declared = self
                        .kernel
                        .active_manifest(&plugin)
                        .is_some_and(|m| m.permissions.declares.iter().any(|d| d.id == perm));
                    if !declared {
                        return Err(RuntimeError::PermissionDenied {
                            plugin,
                            capability: perm.to_owned(),
                            reason: "undeclared write permission".into(),
                        });
                    }
                    self.permissions
                        .check_principal_permission(&principal, perm)
                        .map_err(|reason| RuntimeError::PermissionDenied {
                            plugin: plugin.clone(),
                            capability: perm.to_owned(),
                            reason,
                        })?;
                }
                let (roots, _) = self.resolve_active_workspace_roots().await;
                let Some(root) = roots.first().cloned() else {
                    return Ok(json!({ "status": 409, "error": "workspace root unavailable" }));
                };
                if let Some(expected_tok) = expected_workspace_token.as_deref() {
                    if workspace_token(&root).as_deref() != Some(expected_tok) {
                        return Ok(json!({ "status": 409, "error": "workspace changed" }));
                    }
                }
                let res = tokio::task::spawn_blocking(move || {
                    write_atomic_file(
                        &root,
                        &rel_path,
                        &content,
                        expected_file_version.as_deref(),
                        create_dirs,
                    )
                })
                .await
                .map_err(|e| RuntimeError::Other(e.to_string()))?;
                match res {
                    Ok(val) => Ok(val),
                    Err((status, error)) => Ok(json!({ "status": status, "error": error })),
                }
            }
            WorkspaceFsRequest::FingerprintDiff {
                watcher_id,
                scopes,
                dirs,
                skip_names,
            } => {
                if watcher_id.trim().is_empty() || watcher_id.len() > 128 {
                    return Err(RuntimeError::Other("invalid watcher_id".into()));
                }
                if dirs.len() > 16 {
                    return Err(RuntimeError::Other("too many watched dirs".into()));
                }
                let mut pairs: Vec<(PathBuf, Vec<String>)> = Vec::new();
                for s in scopes {
                    if s == FsScope::UserHome && self.is_cloud() {
                        continue;
                    }
                    let (roots, _) = self
                        .resolve_roots_for_scope(s, &principal, None, false)
                        .await?;
                    let filtered_dirs: Vec<String> = if s == FsScope::UserHome {
                        dirs.iter()
                            .filter(|d| check_user_home_rel(d).is_ok())
                            .cloned()
                            .collect()
                    } else {
                        dirs.clone()
                    };
                    for r in roots {
                        pairs.push((r, filtered_dirs.clone()));
                    }
                }
                let (hash, file_count) = tokio::task::spawn_blocking(move || {
                    let mut combined_hash = sha2::Sha256::new();
                    use sha2::Digest;
                    let mut total = 0usize;
                    for (root, rel_dirs) in pairs {
                        let (h, c) = compute_dirs_fingerprint(&[root], &rel_dirs, &skip_names);
                        combined_hash.update(h.as_bytes());
                        combined_hash.update([0]);
                        total += c;
                    }
                    (
                        crate::workspace_fs_ops::hex_digest(combined_hash.finalize()),
                        total,
                    )
                })
                .await
                .map_err(|e| RuntimeError::Other(e.to_string()))?;

                let activation = self.kernel.execution_activation(&plugin).unwrap_or(0);
                self.ensure_watcher_cleanup(&plugin, activation);
                let (changed, initialized) = {
                    let mut guard = self
                        .watchers
                        .lock()
                        .map_err(|_| RuntimeError::Other("watcher lock poisoned".into()))?;
                    let key = (plugin, activation, watcher_id);
                    match guard.hashes.insert(key, hash.clone()) {
                        None => (false, true),
                        Some(prev) => (prev != hash, false),
                    }
                };
                Ok(json!({
                    "changed": changed,
                    "initialized": initialized,
                    "hash": hash,
                    "file_count": file_count,
                }))
            }
        }
    }
}

fn map_fs_err(plugin: &str, code: u16, msg: String) -> RuntimeError {
    if code == 403 {
        RuntimeError::PermissionDenied {
            plugin: plugin.to_owned(),
            capability: CAP_WORKSPACE_FS.into(),
            reason: msg,
        }
    } else {
        RuntimeError::Other(msg)
    }
}

#[cfg(test)]
#[path = "workspace_fs_port_tests.rs"]
mod tests;
