//! Historical tenant-wide records need an authenticated assignment before
//! the owner's guest may read them. Never return unrelated users' records.
use super::*;
use agistack_runtime::{PluginHttpRequest, ResourceOrigin};
use sha2::{Digest, Sha256};

fn key(id: &str) -> String {
    format!("legacy:bot:{:x}", Sha256::digest(id.as_bytes()))
}
fn digest(row: &Value) -> String {
    format!("{:x}", Sha256::digest(row.to_string()))
}

fn source(origin: &ResourceOrigin) -> RuntimeResult<&PluginHttpRequest> {
    match origin {
        ResourceOrigin::Route(r) if r.relative_path == "/legacy" => Ok(r),
        _ => Err(denied()),
    }
}

pub(super) async fn read(
    h: &ScopedHostApi,
    p: &PrincipalContext,
    origin: &ResourceOrigin,
) -> RuntimeResult<Value> {
    let route = source(origin)?;
    let tenant = &p.tenant_id;
    let admin = p.is_platform_superadmin();
    let state = h
        .storage_get(tenant, "bot_state:v1")
        .await?
        .unwrap_or_else(|| json!({"bots":[]}));
    let rows = state["bots"].as_array().ok_or_else(denied)?;
    if route.method == "GET" {
        if admin && route.query_param("export") == Some("1") {
            return Ok(json!({"export":state}));
        }
        let mut available = vec![];
        for row in rows {
            let id = row["id"].as_str().ok_or_else(denied)?;
            let assigned = h.storage_get(tenant, &key(id)).await?;
            if admin
                || assigned
                    .as_ref()
                    .is_some_and(|a| a["assignee"] == p.user_id && a["digest"] == digest(row))
            {
                available.push(
                    json!({"id":id,"name":row["name"],"digest":digest(row),"assignment":assigned}),
                );
            }
        }
        return Ok(json!({"available":available}));
    }
    if route.method != "POST" {
        return Err(denied());
    }
    let body: Value = route.json_body().map_err(|_| denied())?;
    let id = body["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(denied)?;
    let key = key(id);
    let existing = h.storage_get(tenant, &key).await?;
    let assignee = match body.get("assignee") {
        Some(v) if admin => v
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(denied)?,
        None if existing
            .as_ref()
            .is_some_and(|a| a["assignee"] == p.user_id) =>
        {
            &p.user_id
        }
        _ => return Err(denied()),
    };
    let mut found = rows.iter().filter(|row| row["id"] == id);
    let Some(row) = found.next() else {
        return Ok(json!({"stale":true}));
    };
    let digest = digest(row);
    let assignment = json!({"digest":digest,"assignee":assignee});
    if found.next().is_some()
        || body["digest"] != digest
        || existing.as_ref().is_some_and(|old| old != &assignment)
    {
        return Ok(json!({"stale":true}));
    }
    if existing.is_none() {
        h.storage_set(tenant, &key, assignment.clone()).await?;
    }
    if assignee == p.user_id {
        Ok(json!({"record":row}))
    } else {
        Ok(json!({"assignment":assignment}))
    }
}
