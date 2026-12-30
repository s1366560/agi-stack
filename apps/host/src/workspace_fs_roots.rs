//! Root resolution helpers for `workspace_fs_port` covering active workspace,
//! Host-attested turn context (`session_call`), session binding (`session`),
//! Desktop draft preview (`selection`), and non-cloud `user_home`.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use agistack_agent_runtime_contracts::{AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_CMD_AUTHORIZE};
use agistack_core::agent::session::SessionWorkspaceBinding;
use agistack_dev_workspace_contracts::{DEV_WORKSPACE_PLUGIN_ID, TOPIC_WORKSPACE_SNAPSHOT};
use agistack_runtime::{EventEnvelope, PrincipalContext, RuntimeError, RuntimeResult};
use agistack_workspace_policy::dev_workspace_fs::{
    validate_mounted_root, validate_workspace_root_allowed,
};
use serde_json::{json, Value};

use super::{user_home_dir, FsScope, WorkspaceFsAuthority, CAP_WORKSPACE_FS};

impl WorkspaceFsAuthority {
    pub(super) async fn resolve_active_workspace_roots(&self) -> (Vec<PathBuf>, u32) {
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

    pub(super) async fn resolve_session_call_roots(
        &self,
        principal: &PrincipalContext,
    ) -> RuntimeResult<Vec<PathBuf>> {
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
                binding_pair.as_ref().map(|b| (sid.as_str(), b.as_ref())),
            )
        })
        .await
        .map_err(|e| RuntimeError::Other(e.to_string()))?
    }

    pub(super) async fn resolve_session_roots(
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
            let binding: SessionWorkspaceBinding = serde_json::from_value(val.clone())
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

    pub(super) async fn resolve_selection_roots(
        &self,
        caller_plugin: &str,
        principal: &PrincipalContext,
        raw_selection: Option<&Value>,
    ) -> RuntimeResult<Vec<PathBuf>> {
        let denied = || RuntimeError::PermissionDenied {
            plugin: "host.workspace_fs".into(),
            capability: CAP_WORKSPACE_FS.into(),
            reason: "workspace selection unavailable".into(),
        };
        if !self.is_dynamic()
            || principal.tenant_id != "default"
            || !principal.is_platform_superadmin()
            || self
                .permissions
                .check_principal_permission(principal, "agistack.dev-workspace:read")
                .is_err()
        {
            return Err(denied());
        }
        let Some(sel_val) = raw_selection else {
            return Err(RuntimeError::Other("invalid workspace selection".into()));
        };
        let selection: SessionWorkspaceBinding = serde_json::from_value(sel_val.clone())
            .map_err(|_| RuntimeError::Other("invalid workspace selection".into()))?;
        let snap_env = EventEnvelope::new(
            TOPIC_WORKSPACE_SNAPSHOT,
            caller_plugin,
            principal,
            json!({ "selection": selection }),
        );
        let mut result = self
            .kernel
            .events()
            .request_to_in(self.kernel.scope(), DEV_WORKSPACE_PLUGIN_ID, snap_env)
            .await
            .map_err(|_| denied())?;
        let binding: SessionWorkspaceBinding =
            serde_json::from_value(result["binding"].take()).map_err(|_| denied())?;
        if binding.workspace_id != selection.workspace_id
            || binding.revision != selection.revision
            || binding.folders.is_empty()
            || binding.folders.len() != selection.folders.len()
            || binding
                .folders
                .iter()
                .zip(&selection.folders)
                .any(|(a, b)| a.source_root != b.source_root || a.path != b.path)
        {
            return Err(denied());
        }
        let mut out = Vec::with_capacity(binding.folders.len());
        for f in binding.folders {
            let canon = PathBuf::from(f.path).canonicalize().map_err(|_| denied())?;
            validate_mounted_root(&canon).map_err(|_| denied())?;
            out.push(canon);
        }
        Ok(out)
    }

    pub(super) async fn resolve_roots_for_scope(
        &self,
        caller_plugin: &str,
        scope: FsScope,
        principal: &PrincipalContext,
        session_id: Option<&str>,
        create_if_missing: bool,
        selection: Option<&Value>,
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
            FsScope::Selection => Ok((
                self.resolve_selection_roots(caller_plugin, principal, selection)
                    .await?,
                0,
            )),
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

    pub(super) fn check_roots_match_active(
        &self,
        principal: &PrincipalContext,
        raw: &[String],
        active_roots: &[PathBuf],
    ) -> Result<bool, (u16, String)> {
        if self.is_cloud() && !principal.is_platform_superadmin() {
            return Err((
                403,
                "cloud workspace root verification requires platform superadmin".into(),
            ));
        }
        if raw.len() != active_roots.len() {
            return Ok(false);
        }
        let mut parsed = Vec::with_capacity(raw.len());
        for entry in raw {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return Err((400, "workspace path cannot be empty".into()));
            }
            let Ok(canon) = PathBuf::from(trimmed).canonicalize() else {
                return Ok(false);
            };
            if !canon.is_dir() || validate_mounted_root(&canon).is_err() {
                return Ok(false);
            }
            if !parsed.contains(&canon) {
                parsed.push(canon);
            }
        }
        Ok(parsed == active_roots)
    }
}
