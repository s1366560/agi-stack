//! Fail-closed Host EventBus port (`host.workspace_fs`, `host_port:workspace_fs`)
//! giving zero-privilege standalone Wasm/Process guests logical, policy-checked
//! read/write/fingerprint access to authorized workspace roots without ambient FS.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use agistack_runtime::{
    EventEnvelope, HostKernel, PermissionGrantTable, PrincipalContext, RuntimeError, RuntimeResult,
    ScopedIdentityPort, CAP_HOST_PORT_WORKSPACE_FS, HOST_WORKSPACE_FS,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::workspace_fs_ops::{
    compute_dirs_fingerprint, list_dir_entries, list_tree_entries, parse_safe_rel_segments,
    read_text_batch, read_text_file, workspace_token, write_atomic_file, SymlinkPolicy,
    MAX_BATCH_READ_FILES, MAX_READ_BYTES, MAX_TREE_DEPTH, MAX_TREE_ENTRIES,
};

#[path = "workspace_fs_roots.rs"]
mod roots;

pub(super) const CAP_WORKSPACE_FS: &str = "event:request:host.workspace_fs";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FsScope {
    ActiveWorkspace,
    SessionCall,
    Session,
    Selection,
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
        #[serde(default)]
        selection: Option<Value>,
        #[serde(default)]
        check_roots: Vec<String>,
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
        selection: Option<Value>,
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
        #[serde(default)]
        selection: Option<Value>,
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
        #[serde(default)]
        selection: Option<Value>,
        #[serde(default = "default_max_bytes")]
        max_bytes: usize,
        #[serde(default)]
        truncate: bool,
        #[serde(default)]
        include_file_version: bool,
        #[serde(default)]
        symlink_policy: SymlinkPolicy,
    },
    ReadTextBatch {
        scope: FsScope,
        #[serde(default)]
        root_index: usize,
        rel_paths: Vec<String>,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        selection: Option<Value>,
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

pub(super) struct WorkspaceFsAuthority {
    pub(super) kernel: HostKernel,
    pub(super) default_workspace_root: PathBuf,
    pub(super) permissions: PermissionGrantTable,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
    pub(super) dev_workspace_seen: AtomicBool,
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

pub(super) fn user_home_dir() -> Option<PathBuf> {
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
    pub(super) fn is_cloud(&self) -> bool {
        self.kernel.context().label() == "cloud"
    }

    pub(super) fn is_dynamic(&self) -> bool {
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
                selection,
                check_roots,
            } => {
                let (roots, revision) = self
                    .resolve_roots_for_scope(
                        &plugin,
                        scope,
                        &principal,
                        session_id.as_deref(),
                        create_if_missing,
                        selection.as_ref(),
                    )
                    .await?;
                let active_roots = if scope == FsScope::ActiveWorkspace {
                    roots.clone()
                } else {
                    self.resolve_active_workspace_roots().await.0
                };
                let is_primary_active = !roots.is_empty() && roots.first() == active_roots.first();
                let check_match = if check_roots.is_empty() {
                    None
                } else {
                    Some(
                        self.check_roots_match_active(&principal, &check_roots, &active_roots)
                            .map_err(|(code, msg)| map_fs_err(&plugin, code, msg))?,
                    )
                };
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
                let mut out = json!({
                    "roots": items,
                    "revision": revision,
                    "dynamic": self.is_dynamic(),
                    "is_cloud": self.is_cloud(),
                    "is_primary_active": is_primary_active,
                    "caller_superadmin": principal.is_platform_superadmin(),
                });
                if let Some(matched) = check_match {
                    out["check_roots_match_active"] = json!(matched);
                }
                Ok(out)
            }
            WorkspaceFsRequest::ListDir {
                scope,
                root_index,
                rel_path,
                session_id,
                selection,
                symlink_policy,
            } => {
                if scope == FsScope::UserHome {
                    if self.is_cloud() {
                        return Ok(json!({ "exists": false, "entries": [] }));
                    }
                    check_user_home_rel(&rel_path).map_err(|(_, m)| RuntimeError::Other(m))?;
                }
                let (roots, _) = self
                    .resolve_roots_for_scope(
                        &plugin,
                        scope,
                        &principal,
                        session_id.as_deref(),
                        false,
                        selection.as_ref(),
                    )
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
                selection,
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
                    .resolve_roots_for_scope(
                        &plugin,
                        scope,
                        &principal,
                        session_id.as_deref(),
                        false,
                        selection.as_ref(),
                    )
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
                selection,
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
                    .resolve_roots_for_scope(
                        &plugin,
                        scope,
                        &principal,
                        session_id.as_deref(),
                        false,
                        selection.as_ref(),
                    )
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
            WorkspaceFsRequest::ReadTextBatch {
                scope,
                root_index,
                rel_paths,
                session_id,
                selection,
                max_bytes,
                truncate,
                include_file_version,
                symlink_policy,
            } => {
                if rel_paths.len() > MAX_BATCH_READ_FILES {
                    return Err(RuntimeError::Other(
                        "too many files in read_text_batch".into(),
                    ));
                }
                if scope == FsScope::UserHome {
                    if self.is_cloud() {
                        let results = vec![json!({ "exists": false }); rel_paths.len()];
                        return Ok(json!({ "results": results, "next_index": rel_paths.len() }));
                    }
                    for rel in &rel_paths {
                        check_user_home_rel(rel)
                            .map_err(|(code, msg)| map_fs_err(&plugin, code, msg))?;
                    }
                }
                let (roots, _) = self
                    .resolve_roots_for_scope(
                        &plugin,
                        scope,
                        &principal,
                        session_id.as_deref(),
                        false,
                        selection.as_ref(),
                    )
                    .await?;
                let Some(root) = roots.get(root_index).cloned() else {
                    for rel in &rel_paths {
                        parse_safe_rel_segments(rel)
                            .map_err(|(code, msg)| map_fs_err(&plugin, code, msg))?;
                    }
                    let results = vec![json!({ "exists": false }); rel_paths.len()];
                    return Ok(json!({ "results": results, "next_index": rel_paths.len() }));
                };
                tokio::task::spawn_blocking(move || {
                    read_text_batch(
                        &root,
                        &rel_paths,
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
                let Some(perm) = required_permission
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(RuntimeError::PermissionDenied {
                        plugin,
                        capability: CAP_WORKSPACE_FS.into(),
                        reason: "write_atomic requires a declared required_permission".into(),
                    });
                };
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
                        .resolve_roots_for_scope(&plugin, s, &principal, None, false, None)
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
                    let key = (plugin.clone(), activation, watcher_id);
                    if !guard.hashes.contains_key(&key) {
                        let active_count = guard
                            .hashes
                            .keys()
                            .filter(|(p, act, _)| p == &plugin && *act == activation)
                            .count();
                        if active_count >= 16 {
                            return Err(RuntimeError::Other(
                                "too many workspace_fs watchers".into(),
                            ));
                        }
                    }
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
