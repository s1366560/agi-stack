use super::*;
use agistack_sandbox_provider::{
    RecordCoordinatedVolumeVersionSpec, VmSnapshotCreateSpec, VmSnapshotMode,
    WorkspaceActorContext, WorkspaceRecord,
};

fn actor(
    caller: &PrincipalContext,
    scope: &Scope,
    project: &str,
) -> Result<WorkspaceActorContext, Fault> {
    let admin = caller.is_platform_superadmin();
    let select = |requested: Option<&str>, default: &str| {
        let value = requested
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default);
        if !admin && value != default {
            return Err(forbidden());
        }
        if value.is_empty() || value.len() > 128 || value.contains(char::is_control) {
            return Err(invalid("invalid scope"));
        }
        Ok(value.to_owned())
    };
    Ok(WorkspaceActorContext {
        tenant_id: select(scope.tenant_id.as_deref(), &caller.tenant_id)?,
        project_id: select(scope.project_id.as_deref(), project)?,
        user_id: caller.user_id.clone(),
        is_tenant_admin: matches!(caller.role.as_str(), "owner" | "admin"),
        is_platform_superadmin: admin,
    })
}

async fn record(coord: &dyn WorkspaceCoordinationPort, ws: WorkspaceRecord) -> Value {
    let gc = ws.lifecycle_state == "deleting"
        || coord
            .get_volume_gc_entry(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
            .await
            .ok()
            .flatten()
            .is_some();
    let mut row = json!(ws);
    row["gc_pending"] = json!(gc);
    row
}

fn generate_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("ver-{time}-{}", SEQ.fetch_add(1, Ordering::Relaxed))
}

impl State {
    pub(super) async fn workspace(&self, caller: &PrincipalContext, op: Operation) -> Reply {
        use Operation::*;
        let Some(coord) = self.manager.workspace_coordinator() else {
            return match op {
                Workspaces { .. } => Ok(Value::Null),
                Workspace { .. } | Snapshots { .. } | Versions { .. } => Err((
                    Failure::Missing,
                    "workspace coordination is not enabled".into(),
                )),
                _ => Err((
                    Failure::Unsupported,
                    "workspace coordination is not enabled".into(),
                )),
            };
        };
        let scope = match &op {
            Workspaces { scope, .. }
            | Workspace { scope, .. }
            | Snapshots { scope, .. }
            | Versions { scope, .. }
            | CreateSnapshot { scope, .. }
            | RecordVersion { scope, .. }
            | Recover { scope, .. }
            | ReleaseWorkspace { scope, .. } => scope,
            _ => return Err(invalid("unknown workspace resource")),
        };
        let actor = actor(caller, scope, coord.default_project_id())?;
        match op {
            Workspaces { limit, .. } => {
                let list = coord
                    .list_workspaces_for_actor(&actor, limit.clamp(1, 500))
                    .await
                    .map_err(provider)?;
                let mut rows = Vec::with_capacity(list.len());
                for row in list {
                    rows.push(record(coord.as_ref(), row).await);
                }
                Ok(Value::Array(rows))
            }
            Workspace { ref id, .. } | Snapshots { ref id, .. } | Versions { ref id, .. } => {
                let ws = coord
                    .get_workspace_for_actor(&actor, id)
                    .await
                    .map_err(provider)?
                    .ok_or_else(|| (Failure::Missing, "workspace not found".into()))?;
                match op {
                    Snapshots { limit, .. } => Ok(json!(coord
                        .list_vm_snapshots(&ws.tenant_id, &ws.project_id, id, limit.clamp(1, 500))
                        .await
                        .map_err(provider)?)),
                    Versions { limit, .. } => Ok(json!(coord
                        .list_volume_versions(
                            &ws.tenant_id,
                            &ws.project_id,
                            id,
                            limit.clamp(1, 500)
                        )
                        .await
                        .map_err(provider)?)),
                    _ => Ok(record(coord.as_ref(), ws).await),
                }
            }
            CreateSnapshot {
                id,
                fs_only,
                name,
                ttl_seconds,
                ..
            } => {
                let mode = if fs_only {
                    VmSnapshotMode::FsOnly
                } else {
                    VmSnapshotMode::Full
                };
                let result = self
                    .manager
                    .create_coordinated_workspace_vm_snapshot(
                        &actor,
                        &id,
                        VmSnapshotCreateSpec {
                            mode,
                            name,
                            ttl_seconds,
                        },
                    )
                    .await
                    .map_err(provider)?;
                let mut row = json!(result.snapshot);
                row["cross_node_ready"] = json!(result.cross_node_ready);
                Ok(row)
            }
            RecordVersion {
                id,
                version_id,
                kind,
                reference,
                verified,
                summary,
                ..
            } => {
                let spec = RecordCoordinatedVolumeVersionSpec {
                    version_id: version_id.unwrap_or_else(generate_id),
                    version_kind: kind,
                    ref_value: reference,
                    verified_durable: verified,
                    summary_json: summary,
                };
                Ok(json!(self
                    .manager
                    .record_coordinated_workspace_volume_version(&actor, &id, spec)
                    .await
                    .map_err(provider)?))
            }
            Recover {
                id,
                reason,
                confirmed,
                ..
            } => Ok(json!(self
                .manager
                .admin_recover_reconciling_workspace(&actor, &id, &reason, confirmed)
                .await
                .map_err(provider)?)),
            ReleaseWorkspace { id, .. } => Ok(json!(self
                .manager
                .delete_coordinated_workspace(&actor, &id)
                .await
                .map_err(provider)?)),
            _ => Err(invalid("unknown workspace operation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_scope_is_derived_from_caller_and_coordinator() {
        let mut caller = PrincipalContext::local_desktop();
        caller.auth_method = "jwt".into();
        caller.tenant_id = "a".into();
        let resolved = actor(&caller, &Scope::default(), "project").unwrap();
        assert_eq!(resolved.tenant_id, "a");
        assert_eq!(resolved.project_id, "project");
        assert!(resolved.is_tenant_admin);
        assert!(!resolved.is_platform_superadmin);
        assert!(actor(
            &caller,
            &Scope {
                tenant_id: Some("b".into()),
                project_id: None
            },
            "project"
        )
        .is_err());
        assert!(actor(
            &caller,
            &Scope {
                tenant_id: None,
                project_id: Some("other".into())
            },
            "project"
        )
        .is_err());
    }
}
