use super::*;
// Match every resource selector against the authenticated request. A guest
// cannot use a read invocation to perform a write or swap another lease ID.
pub(super) fn authorized(
    origin: &agistack_runtime::ResourceOrigin,
    caller: &PrincipalContext,
    op: &Operation,
) -> bool {
    use Operation::*;
    let agistack_runtime::ResourceOrigin::Route(route) = origin else {
        return false;
    };
    if route.plugin_id != PLUGIN
        || &route.principal != caller
        || caller.auth_method == "session_tool"
    {
        return false;
    }
    use agistack_cloud_sandbox_contracts::{
        CreateWorkspaceVmSnapshotRequest, RecordWorkspaceVolumeVersionRequest,
        RecoverWorkspaceRequest,
    };
    let bound = |param: &str, id: &String| route.path_params.get(param) == Some(id);
    let scope_matches = |scope: &Scope, tenant: Option<&String>| {
        scope.tenant_id.as_ref() == tenant.or_else(|| route.query.get("tenant_id"))
            && scope.project_id.as_ref()
                == route
                    .query
                    .get("project_id")
                    .or_else(|| route.headers.get("x-agistack-project-id"))
    };
    let path = route
        .relative_path
        .trim_matches('/')
        .split('/')
        .collect::<Vec<_>>();
    match (route.method.as_str(), path.as_slice(), op) {
        ("GET", ["status"], Inspect)
        | ("GET", ["providers"], Drivers)
        | ("GET", ["sandboxes"], Leases) => true,
        ("GET", ["workspaces"], Workspaces { scope, .. }) => scope_matches(scope, None),
        ("GET", ["workspaces", _], Workspace { id, scope })
        | (
            "GET",
            ["workspaces", _] | ["workspaces", _, "snapshots"],
            Snapshots { id, scope, .. },
        )
        | ("GET", ["workspaces", _] | ["workspaces", _, "versions"], Versions { id, scope, .. }) => {
            bound("workspace_id", id) && scope_matches(scope, None)
        }
        ("POST", ["configure" | "test"], ReadConfiguration)
        | ("POST", ["configure"], Transition { .. })
        | ("POST", ["test"], Probe { .. }) => true,
        ("POST", ["sandboxes", _, "pause"], Pause { id })
        | ("POST", ["sandboxes", _, "resume"], Resume { id })
        | ("DELETE", ["sandboxes", _], Destroy { id }) => bound("sandbox_id", id),
        (
            "POST",
            ["workspaces", _, "snapshots"],
            CreateSnapshot {
                id,
                scope,
                fs_only,
                name,
                ttl_seconds,
            },
        ) => {
            let draft: CreateWorkspaceVmSnapshotRequest = if route.body.is_empty() {
                Default::default()
            } else if let Ok(body) = serde_json::from_slice(&route.body) {
                body
            } else {
                return false;
            };
            let mode = match draft
                .mode
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "" | "full" => false,
                "fs_only" | "fs-only" => true,
                _ => return false,
            };
            bound("workspace_id", id)
                && scope_matches(scope, None)
                && mode == *fs_only
                && name == &draft.name
                && ttl_seconds == &draft.ttl_seconds
        }
        (
            "POST",
            ["workspaces", _, "versions"],
            RecordVersion {
                id,
                scope,
                version_id,
                kind,
                reference,
                verified,
                summary,
            },
        ) => {
            let Ok(draft) =
                serde_json::from_slice::<RecordWorkspaceVolumeVersionRequest>(&route.body)
            else {
                return false;
            };
            bound("workspace_id", id)
                && scope_matches(scope, None)
                && version_id.as_deref()
                    == draft
                        .version_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                && kind == &draft.version_kind.trim().to_ascii_lowercase()
                && reference == draft.ref_value.trim()
                && *verified == draft.verified_durable
                && summary == &draft.summary
        }
        (
            "POST",
            ["workspaces", _, "recover"],
            Recover {
                id,
                scope,
                reason,
                confirmed,
            },
        ) => {
            let Ok(draft) = serde_json::from_slice::<RecoverWorkspaceRequest>(&route.body) else {
                return false;
            };
            bound("workspace_id", id)
                && scope_matches(scope, draft.tenant_id.as_ref())
                && reason == &draft.reason
                && *confirmed == draft.confirm_cube_master_checked
        }
        ("DELETE", ["workspaces", _], ReleaseWorkspace { id, scope }) => {
            bound("workspace_id", id) && scope_matches(scope, None)
        }
        _ => false,
    }
}

// A submitted key is usable only with the endpoint, driver and options the
// operator actually submitted. Never trust a guest to bind a secret to a URL.
pub(super) fn authorized_key(
    origin: &agistack_runtime::ResourceOrigin,
    current: &Configuration,
    draft: Option<&Configuration>,
) -> Result<Option<String>, Fault> {
    let agistack_runtime::ResourceOrigin::Route(req) = origin else {
        return Err(forbidden());
    };
    if req.body.is_empty() {
        return if draft.is_none() && req.relative_path == "/test" {
            Ok(None)
        } else {
            Err(forbidden())
        };
    }
    let patch: agistack_cloud_sandbox_contracts::ConfigureCloudSandboxRequest =
        serde_json::from_slice(&req.body).map_err(|_| invalid("invalid sandbox configuration"))?;
    if req.relative_path == "/test" && patch.active_provider.is_none() {
        return Err(forbidden());
    }
    let mut expected = current.clone();
    expected.apply_request(&patch);
    if expected.persistence_mode == "durable_volume" {
        if patch.fallback_enabled == Some(true)
            || patch
                .fallback_provider
                .as_ref()
                .is_some_and(|v| !v.trim().is_empty())
        {
            return Err(forbidden());
        }
        expected.fallback_enabled = false;
        expected.fallback_provider = None;
    }
    if draft != Some(&expected) {
        return Err(forbidden());
    }
    Ok(patch.cubesandbox_api_key.map(|v| v.trim().to_owned()))
}
