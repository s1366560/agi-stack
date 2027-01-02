use super::*;

fn parse_snapshot(raw: Option<&str>) -> Outcome<bool> {
    match raw.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "" | "full" => Ok(false),
        "fs-only" | "fs_only" => Ok(true),
        _ => Err(error(
            400,
            "invalid VM snapshot mode; expected 'full' or 'fs-only'",
        )),
    }
}

fn identifier(value: &str) -> Outcome<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 256 || value.contains(char::is_control) {
        return Err(error(400, "invalid workspace identifier or reference"));
    }
    Ok(value.to_owned())
}

fn workspace(mut row: Value) -> Outcome<CloudWorkspaceDto> {
    row["gc_pending"] = json!(row["gc_pending"] == true || row["lifecycle_state"] == "deleting");
    decode(row)
}

fn snapshot(mut row: Value) -> Outcome<CloudWorkspaceVmSnapshotDto> {
    let status = row["remote_status"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let local = row["backend"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case("xfs"));
    let remote = match status.as_str() {
        _ if local => "local_only",
        "pending" => "pending",
        "inprogress" | "in_progress" | "uploading" => "inprogress",
        "ready" => "ready",
        "failed" | "error" => "failed",
        _ => "local_only",
    };
    row["remote_status"] = json!(remote);
    row["cross_node_ready"] = json!(remote == "ready" && row["cross_node_ready"] != false);
    row["covers_external_volume"] = json!(false);
    row["attached_volume_ids"] = json!(row["attached_volume_ids_json"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>());
    decode(row)
}

fn version(mut row: Value) -> Outcome<CloudWorkspaceVolumeVersionDto> {
    row["summary"] = row["summary_json"].take();
    decode(row)
}

async fn snapshots(
    host: &impl Port,
    scope: &Scope,
    id: &str,
    limit: i64,
) -> Outcome<Vec<CloudWorkspaceVmSnapshotDto>> {
    let raw = host
        .call(Operation::Snapshots {
            scope: scope.clone(),
            id: id.into(),
            limit,
        })
        .await?;
    decode::<Vec<Value>>(raw)?
        .into_iter()
        .map(snapshot)
        .collect()
}
async fn versions(
    host: &impl Port,
    scope: &Scope,
    id: &str,
    limit: i64,
) -> Outcome<Vec<CloudWorkspaceVolumeVersionDto>> {
    let raw = host
        .call(Operation::Versions {
            scope: scope.clone(),
            id: id.into(),
            limit,
        })
        .await?;
    decode::<Vec<Value>>(raw)?
        .into_iter()
        .map(version)
        .collect()
}

pub(super) async fn dispatch(
    req: &Request,
    method: &str,
    path: &[&str],
    host: &impl Port,
) -> Outcome<Response> {
    let limit = req
        .query
        .get("limit")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let mut scope = Scope {
        tenant_id: req.query.get("tenant_id").cloned(),
        project_id: req
            .query
            .get("project_id")
            .or_else(|| req.headers.get("x-agistack-project-id"))
            .cloned(),
    };
    if method == "GET" && path.is_empty() {
        let raw = host.call(Operation::Workspaces { scope, limit }).await?;
        let rows: Option<Vec<Value>> = decode(raw)?;
        let coordinated = rows.is_some();
        let workspaces = rows
            .unwrap_or_default()
            .into_iter()
            .map(workspace)
            .collect::<Outcome<_>>()?;
        return Ok(response(
            200,
            CloudWorkspaceListResponse {
                coordinated,
                workspaces,
            },
        ));
    }
    let id = identifier(
        req.path_params
            .get("workspace_id")
            .map(String::as_str)
            .or_else(|| path.first().copied())
            .unwrap_or_default(),
    )?;
    match (method, path) {
        ("GET", [_]) => {
            let row = host
                .call(Operation::Workspace {
                    scope: scope.clone(),
                    id: id.clone(),
                })
                .await?;
            let workspace = workspace(row)?;
            let vm_snapshots = snapshots(host, &scope, &id, 100).await?;
            let volume_versions = versions(host, &scope, &id, 100).await?;
            Ok(response(
                200,
                CloudWorkspaceDetailDto {
                    workspace,
                    vm_snapshots,
                    volume_versions,
                },
            ))
        }
        ("GET", [_, "snapshots"]) => {
            let rows = snapshots(host, &scope, &id, limit).await?;
            Ok(response(
                200,
                json!({"workspace_id":id,"covers_external_volume":false,"vm_snapshots":rows}),
            ))
        }
        ("POST", [_, "snapshots"]) => {
            let draft: CreateWorkspaceVmSnapshotRequest = if req.body.is_empty() {
                Default::default()
            } else {
                body(req)?
            };
            let fs_only = parse_snapshot(draft.mode.as_deref())?;
            let raw = host
                .call(Operation::CreateSnapshot {
                    scope,
                    id,
                    fs_only,
                    name: draft.name,
                    ttl_seconds: draft.ttl_seconds,
                })
                .await?;
            Ok(response(201, snapshot(raw)?))
        }
        ("GET", [_, "versions"]) => {
            let rows = versions(host, &scope, &id, limit).await?;
            Ok(response(
                200,
                json!({"workspace_id":id,"volume_versions":rows}),
            ))
        }
        ("POST", [_, "versions"]) => {
            let draft: RecordWorkspaceVolumeVersionRequest = body(req)?;
            let kind = draft.version_kind.trim().to_ascii_lowercase();
            if !matches!(
                kind.as_str(),
                "git_commit" | "storage_native_clone" | "backup_checkpoint"
            ) {
                return Err(error(400, "invalid version_kind"));
            }
            let version_id = draft
                .version_id
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .map(identifier)
                .transpose()?;
            let raw = host
                .call(Operation::RecordVersion {
                    scope,
                    id,
                    version_id,
                    kind,
                    reference: identifier(&draft.ref_value)?,
                    verified: draft.verified_durable,
                    summary: draft.summary,
                })
                .await?;
            Ok(response(201, version(raw)?))
        }
        ("POST", [_, "recover"]) => {
            let draft: RecoverWorkspaceRequest = body(req)?;
            scope.tenant_id = draft.tenant_id.or(scope.tenant_id);
            let raw = host
                .call(Operation::Recover {
                    scope,
                    id,
                    reason: draft.reason,
                    confirmed: draft.confirm_cube_master_checked,
                })
                .await?;
            Ok(response(
                200,
                json!({
                    "ok":true, "workspace_id":raw["workspace_id"],"previous_intent_id":raw["previous_intent_id"],
                    "lifecycle_state":raw["lifecycle_state"],"recovered":raw["recovered"],
                }),
            ))
        }
        ("DELETE", [_]) => {
            let mut raw = host.call(Operation::ReleaseWorkspace { scope, id }).await?;
            raw["ok"] = json!(true);
            let dto: DeleteWorkspaceResponse = decode(raw)?;
            Ok(response(if dto.gc_pending { 202 } else { 200 }, dto))
        }
        _ => Err(Response::not_found()),
    }
}
